# 47 — A smaller first research session for rc.6

**Working scope after v1.0.0-rc.5.** This is a candidate plan and evidence log.
[44](44-post-rc5-engineering-roadmap.md) orders the engineering work.
[45](45-meta-hillclimb-protocol.md) defines the independent measures.
Use [46](46-v1-rc5-qualification-report.md) for the prior release only.

## Decision before changing MCP instructions

The development pilot identified an avoidable fixed cost. A full-profile
initialization repeats the transport pitch and lists tools already described
by discovery. The client pays for it on every fresh session. Test one change
to this text. Keep advice for blocked and empty pages, public batch input,
key handling, onboarding, evidence grants and citations. Give agents a rule
for choosing ranked versus literal retrieval and interpreting absence.
Leave the core profile, tool descriptors, capabilities, negotiated protocol,
answers, error payloads, evidence bytes and client strategy alone.

Use the released macOS arm64 Cronet archive and a release-mode Cronet build.
Freeze the Wave 3 runner and judge across both runs. Run the eight answerable
and four unavailable tasks five times on each surface in fresh state. Use
the same tokenizer and count every emitted reply, including setup, imports,
failures and retries. The primary outcome is verified **MCP** deliveries
within **2,000 tokens**. Retain every previously passing task, gain at least
one task consistently, preserve all correct abstentions and require unchanged
origin request counts. Report 1,200 and 4,000 tokens and CLI controls as well.
Keep failed attempts in the denominator. Verify a lower initialization cost
directly and check that the answer passages still match independent review.

The pilot informed this choice. This is a regression panel. Its scripted client
already knows the tools, so it cannot measure the impact of the wording on
tool selection, a full catalog discovery session or a new reader's answers.
Report discovery cost separately. Do not generalize to live sites or claim
the same savings per call in a long-running session.
