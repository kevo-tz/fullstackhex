## gstack (REQUIRED — global install)

**Before doing ANY work, verify gstack is installed:**

```bash
test -d ~/.claude/skills/gstack/bin && echo "GSTACK_OK" || echo "GSTACK_MISSING"
```

If GSTACK_MISSING: STOP. Do not proceed. Tell the user:

> gstack is required for all AI-assisted work in this repo.
> Install it:
> ```bash
> git clone --depth 1 https://github.com/garrytan/gstack.git ~/.claude/skills/gstack
> cd ~/.claude/skills/gstack && ./setup --team
> ```
> Then restart your AI coding tool.

Do not skip skills, ignore gstack errors, or work around missing gstack.

Using gstack skills: After install, skills like /qa, /ship, /review, /investigate,
and /browse are available. Use /browse for all web browsing.
Use ~/.claude/skills/gstack/... for gstack file paths (the global path).

## Skill routing

When the user's request matches an available skill, invoke it via the Skill tool. The skill has multi-step workflows, checklists, and quality gates that produce better results than an ad-hoc answer. When in doubt, invoke the skill. A false positive is cheaper than a false negative.

Key routing rules:
- Product ideas, "is this worth building", brainstorming → invoke /office-hours
- Strategy, scope, "think bigger", "what should we build" → invoke /plan-ceo-review
- Architecture, "does this design make sense" → invoke /plan-eng-review
- Design system, brand, "how should this look" → invoke /design-consultation
- Design review of a plan → invoke /plan-design-review
- Developer experience of a plan → invoke /plan-devex-review
- "Review everything", full review pipeline → invoke /autoplan
- Bugs, errors, "why is this broken", "wtf", "this doesn't work" → invoke /investigate
- Test the site, find bugs, "does this work" → invoke /qa (or /qa-only for report only)
- Code review, check the diff, "look at my changes" → invoke /review
- Visual polish, design audit, "this looks off" → invoke /design-review
- Developer experience audit, try onboarding → invoke /devex-review
- Ship, deploy, create a PR, "send it" → invoke /ship
- Merge + deploy + verify → invoke /land-and-deploy
- Configure deployment → invoke /setup-deploy
- Post-deploy monitoring → invoke /canary
- Update docs after shipping → invoke /document-release
- Weekly retro, "how'd we do" → invoke /retro
- Second opinion, codex review → invoke /codex
- Safety mode, careful mode, lock it down → invoke /careful or /guard
- Restrict edits to a directory → invoke /freeze or /unfreeze
- Upgrade gstack → invoke /gstack-upgrade
- Save progress, "save my work" → invoke /context-save
- Resume, restore, "where was I" → invoke /context-restore
- Security audit, OWASP, "is this secure" → invoke /cso
- Make a PDF, document, publication → invoke /make-pdf
- Launch real browser for QA → invoke /open-gstack-browser
- Import cookies for authenticated testing → invoke /setup-browser-cookies
- Performance regression, page speed, benchmarks → invoke /benchmark
- Review what gstack has learned → invoke /learn
- Tune question sensitivity → invoke /plan-tune
- Code quality dashboard → invoke /health
- Pair a remote AI agent with your browser → invoke /pair-agent
- Knowledge base setup for AI agents → invoke /setup-gbrain

## Health Stack

All commands match CI exactly. Run `make check` before pushing for full CI preflight.

- lint: cd backend && cargo fmt --all -- --check
- lint: cd backend && cargo clippy --locked --all-targets --all-features -- -D warnings
- lint: cd py-api && uv run ruff check .
- lint: cd py-api && uv run ruff format --check .
- lint: cd frontend && bun run lint
- typecheck: cd frontend && bun run typecheck
- test: cd backend && cargo test --locked --workspace
- test: cd py-api && uv run pytest
- test: cd frontend && bun run test
- deadcode: cd frontend && bunx knip
- shell: shellcheck -x --source-path=scripts/ scripts/*.sh

<!-- harness-kit:start -->
# Multi-model harness

Do the core work yourself, and use the other roles only as described.

## Roles
- **You (main session):** plan, write code, own the task.
- **Advisor:** if the advisor tool is available, consult it before committing to an approach on anything non-trivial, when the same error recurs, and before declaring the task done. Not for routine edits.
- **verifier subagent (Haiku):** delegate test runs, lints and builds to it. Never say tests pass unless the verifier reported `RESULT: PASS` with real output.
- **skeptic subagent (Opus):** adversarial review of the full pending change before every commit.

## Rules
1. **Work autonomously.** Permissions run in auto mode, so don't stop to ask before routine edits or commands. Stop and ask me before anything destructive or hard to reverse, or when the goal is ambiguous.
2. **Commit gate (git repos only).** Before `git commit`: run the verifier, then the skeptic, telling it the goal of the change and quoting the verifier output. When the skeptic ends with `VERDICT: approved`, a hook records approval for exactly that change; any later edit voids it. On `rejected`, fix the findings and re-run both. After 3 rejections of the same change, stop and ask me. Never write the approval marker or run `harness-kit.py approve` yourself; a hook blocks it.
3. **Report honestly.** Quote verifier output. Say `NOT RUN` when something was not run.
<!-- harness-kit:end -->
