---
name: code-audit
description: Hostile code audit / hostile review of a change or feature before it is committed or merged. Use when asked for a "hostile review", "hostile audit", "code audit", a persona review (security, API contract, hostile QA, concurrency, data integrity, maintainer), or when a bead's acceptance criteria name the code-audit skill. Runs claim extraction, independent verification, adversarial personas and a skeptic pass with subagents, grades findings, and writes a report to .audit/.
---

# Hostile code audit

This project requires a hostile review of code before every commit. This skill
is how that review runs. It replaces the `anthropic-skills:code-audit` skill used
in 2026-09, which is no longer available; it is rebuilt from the records of the
runs that used it (beads memories `persist-mesh-contacts-*-hostile-audit`) and
keeps the lessons those runs learned the hard way.

You are the **Director**. You scope the audit, brief subagents, merge their
output, triage, fix, and write the report. Subagents do the reading and the
adversarial thinking.

## Pick a mode

| Mode | When | Shape |
|---|---|---|
| **Light** (default for ordinary commits) | A normal fix or feature PR | 2 independent hostile reviewers in parallel → fix → another round with fresh reviewers until a round finds nothing Medium or above |
| **Full** | Sensitive surfaces (untrusted input, auth, file upload, restore/migration, process restart, anything irreversible), a bead or the user asks for it, or a Light round keeps finding Critical/High | The full pipeline below |
| **Targeted** | Finishing an earlier audit that didn't complete | Only the named personas, plus extraction/verification for the files they cover |

Say which mode you chose and why in one line before starting. If the user named
personas or a mode, use theirs.

Use the **Agent** tool for every subagent, sending parallel ones as multiple
tool calls in one message. Do **not** use the Workflow tool from this skill:
loading a skill is not the user opting into a workflow run.

## Full pipeline

### 0. Set up

1. Pick a slug: `<feature>-<YYYY-MM-DD>` (append `-phaseN` / `-roundN` if needed).
2. Make sure `.audit/` is ignored: `git check-ignore -q .audit/x` must succeed.
   If it doesn't, add `.audit/` to `.gitignore` and tell the user. Never commit
   audit output.
3. Create `.audit/<slug>/` and write `SCOPE.md`: the files and functions under
   audit (with line ranges), the base commit (`git rev-parse HEAD`), the spec,
   issue or PR the change claims to satisfy, and anything explicitly out of
   scope.

### 1. Extract claims (1–3 extractor agents, split by file)

Each extractor lists **every claim** the code makes: doc comments, function
names, error messages, log text, test names and assertions, CHANGELOG/docs
lines, and the spec/issue requirements the change says it meets. One claim per
line in its **own file**, `.audit/<slug>/claims-<extractor>.jsonl`:

```json
{"id":"C-a-017","file":"crates/x/src/lib.rs","line":412,"kind":"doc|behaviour|invariant|requirement|test","claim":"..."}
```

The Director concatenates them into `claims.jsonl`.

### 2. Verify claims (2–3 independent verifier agents)

Split claims between verifiers so every claim has at least one, and sensitive
ones two. For each: `true`, `false`, or `unverifiable`, with evidence
(`file:line`, and for runtime behaviour an **executed** repro: a test, a
`cargo test` run, a script). A verifier that only reads code says so. Each
writes `verdicts-<verifier>.jsonl`.

### 3. Personas (run in parallel)

Give each persona the scope, the code locations, and the claims file. **Do not
give them your conclusions or the verifiers' verdicts**: you want a read that
isn't anchored on yours.

| Persona | Hunts for |
|---|---|
| **Maintainer** | Misleading names/docs, dead or unreachable arms, duplication, changes that will be broken by the next person, missing tests for new branches |
| **Data integrity** | Lost/duplicated/partial writes, ordering, migrations, crash-mid-write states, caches that drift from storage, invariants not enforced |
| **Concurrency** | Races, lock ordering, poisoned mutexes, check-then-act across awaits, cancellation safety, channel back-pressure and silent `try_send` drops |
| **Security** | Trust boundaries, injection (path, SQL, URL, terminal control chars), authz on every route, secrets in logs, redirects, uploads (zip slip, zip bombs, size limits), what an attacker controls |
| **API contract** | Public endpoints/CLI/plugin API behave as documented; status codes, error shapes, idempotency, partial input, versioning and breaking changes |
| **Hostile QA** | Adversarial inputs and sequences: empty, huge, malformed, duplicated, out-of-order calls, double-clicks, retries, restart in the middle; proves each with an executed repro where possible |

Each persona writes **its own file**, `.audit/<slug>/persona-findings-<slug>.jsonl`.
Never let parallel agents append to one shared file: in the 2026-09 Phase 7 run,
four personas sharing one file lost most of their findings to a write race.

```json
{"id":"SEC-03","persona":"security","severity":"critical|high|medium|low","file":"...","line":0,"title":"...","scenario":"concrete input/state -> wrong result","evidence":"repro command/output or file:line","fix":"suggested fix"}
```

### 4. Skeptic pass (1 agent)

A fresh agent re-checks a sample of verifier verdicts (at least 10, more for
small audits) and **every Critical/High persona finding**, trying to overturn
each. Record the sample size and overturn rate. A high overturn rate means
either the verifiers were careless or the code changed under them (see Rules).

### 5. Triage and fix

- Deduplicate findings (two personas finding the same bug is corroboration;
  note it).
- Default policy: **fix Critical, High and Medium** in this change. **File a
  bead for each Low** (`bd create --type=bug|task --priority=3 ...`, with
  file:line and the scenario). Follow the user's policy if they state another.
- Every fix gets a regression test that fails without the fix.
- **After fixing, re-verify** the claims that touch changed code and have a
  fresh agent review the fix itself. In 2026-09 Phase 4 the first fix for a
  Medium finding was itself wrong and was caught only by this step.
- Run the project's full pre-commit gate (see CLAUDE.md) after the fixes.

### 6. Report

Write `.audit/<slug>/REPORT.md`: scope and base commit, mode, agent counts,
claim counts (true/false/unverifiable), skeptic sample and overturn rate, every
finding with severity, status (fixed with test name / bead ID / rejected with
reason), what was **not** covered (e.g. no live hardware, no browser check), and
any process failures. Then:

- Tell the user the Critical/High/Medium findings and what you did about each.
- For a notable audit, record a one-paragraph summary with `bd remember`.
- Update the bead that asked for the audit.

## Light mode

1. Brief **two** reviewer agents in parallel, independently, with the diff
   (`git diff <base>...`) and the files it touches. Ask each for a hostile
   review: bugs, races, security, contract breaks, misleading docs, missing
   tests, graded Critical/High/Medium/Low with a concrete failure scenario.
   Don't share your view of the change.
2. Verify each finding yourself before acting (read the code, run a repro).
   Discard what doesn't hold up and say why.
3. Fix Medium and above; file beads for Low.
4. Run another round with **fresh** reviewers on the updated diff. Stop when a
   round finds nothing Medium or above. Report the number of rounds.
5. Escalate to Full mode if a round finds a Critical, or the change turns out
   to touch a sensitive surface.

No `.audit/` report is required in Light mode; summarise in the PR description.

## Rules learned from earlier runs

- **One file per parallel agent.** The Director merges.
- **Brief with code, not conclusions.** An agent handed your hypothesis returns
  it confirmed.
- **Claims go stale when you fix mid-audit.** Re-verify claims for changed code
  before reporting; otherwise the skeptic overturns them (Phase 7: 40%).
- **Check that tests assert what reached the call.** Mocks that discard their
  arguments (as `MockHost` once did) make tests pass whatever was sent. Prefer
  recording mocks and assert on the recorded arguments and order.
- **Check test helpers too.** A seed helper that never sets the state under
  test makes the test vacuous (Phase 6).
- **Prefer executed repros to reading.** Mark findings proven by reading only
  as such.
- **Say what you couldn't check** (real radios, browser, interactive TTY) in
  the report rather than implying coverage.
- **Never edit an applied SQLite migration** to fix a finding; add a new one
  (see CLAUDE.md).
